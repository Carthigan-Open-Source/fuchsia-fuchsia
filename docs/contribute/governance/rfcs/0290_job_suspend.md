<!-- Generated with `fx rfc` -->
<!-- mdformat off(templates not supported) -->
{% set rfcid = "RFC-0290" %}
{% include "docs/contribute/governance/rfcs/_common/_rfc_header.md" %}
# {{ rfc.name }}: {{ rfc.title }}
{# Fuchsia RFCs use templates to display various fields from _rfcs.yaml. View the #}
{# fully rendered RFCs at https://fuchsia.dev/fuchsia-src/contribute/governance/rfcs #}
<!-- SET the `rfcid` VAR ABOVE. DO NOT EDIT ANYTHING ELSE ABOVE THIS LINE. -->

<!-- mdformat on -->

## Problem Statement

When a Fuchsia system running Starnix enters suspend-to-RAM, `starnix_runner`
must freeze all user-mode execution in the container before releasing activity
wake leases, and resume the container as soon as a hardware wake vector fires. A
large Starnix container runs roughly 160 processes and 3,000 threads under a
single container job.

[`zx_task_suspend`][task_suspend] only accepts thread and process handles; job
support was omitted when it was introduced due to the lack of a use case at the
time. To freeze a container today, `starnix_runner` has to enumerate every
process, acquire ~160 suspend tokens, wait on ~3,000 threads individually while
re-scanning for newly spawned tasks, and close all ~160 tokens on resume, which
cannot atomically stop concurrent process creation in child jobs. Simply
extending `zx_task_suspend`'s eager suspension mechanics to a job handle closes
that race and collapses the userspace loop, but still pays the full freeze cost
and roughly doubles both container resume time and wakeup processing latency.
Leaving sleeping threads asleep (`zx_job_suspend`, proposed here) avoids both
penalties:

| Condition | Syscalls / cycle | Freeze | Resume | Relay -> Lease |
| :-- | :--: | :--: | :--: | :--: |
| Per-process `zx_task_suspend` (today) | ~7,000 | ~21 ms | ~4 ms | ~7 ms |
| Eager job suspend | 3 | ~23 ms | ~9 ms | ~13 ms |
| Lazy `zx_job_suspend` (this RFC) | 3 | ~2.4 ms | ~1.6 ms | ~4.2 ms |

Both eager paths spend over 20 ms on freeze because over 99.9% of container
threads are already asleep in `zx_futex_wait`, `zx_port_wait`, or timer waits
when suspend begins, yet eager suspension interrupts every sleeping thread with
`ZX_ERR_INTERNAL_INTR_RETRY` to park it in `ZX_THREAD_STATE_SUSPENDED`. On wake,
today's per-process path keeps resume to ~4 ms only by closing its ~160 process
tokens in parallel across a worker pool with wake-critical processes ordered
first; closing a single eager job token unblocks all ~3,000 threads serially
from one thread, saturating CPU cores with vDSO syscall-retry thunks in
background processes and starving the threads in `starnix_kernel` and container
services that handle the wakeup event.

Thread and process `zx_task_suspend` wakes sleeping threads today because
suspending a single thread, or a single process that shares its address space
and futexes with live peers (as in Starnix), leaves live threads contending on
the same user-space locks and ports, and debuggers suspending a process read
every thread's registers right away anyway. Whole-job power management does
neither: it suspends the entire job (and every shared-futex group in it)
together and never touches thread registers on the suspend or resume path. We
need a job suspension primitive that freezes and resumes an entire job subtree
atomically, lets the kernel leave sleeping threads asleep across freeze and
resume, and matches and composes with `zx_task_suspend` on processes and
threads. Checkpoint/restore and process migration are out of scope.

## Summary

This RFC introduces `zx_job_suspend(handle, &token)` and the `ZX_JOB_SUSPENDED`
job signal. `zx_job_suspend` suspends a job and all current and newly created
processes, threads, and child jobs in its subtree, asserting `ZX_JOB_SUSPENDED`
once every thread in the subtree is quiescent and releasing that suspension when
`token` is closed.

`zx_job_suspend` presents the same observable suspended-thread contract as
`zx_task_suspend`: once suspended, started non-exception threads in the job
assert `ZX_THREAD_SUSPENDED` (clearing `ZX_THREAD_RUNNING`), report
`ZX_THREAD_STATE_SUSPENDED` in `ZX_INFO_THREAD`, and support
`zx_thread_read_state` and `zx_thread_write_state`, and `zx_job_suspend`
composes in any order with `zx_task_suspend` on processes and threads without
flickering `ZX_THREAD_SUSPENDED` or `ZX_JOB_SUSPENDED`. Because `zx_job_suspend`
freezes the whole job together, the kernel can leave sleeping threads asleep
across freeze and resume instead of waking them to park and retry syscalls.

## Stakeholders

_Facilitator:_

- abdulla@google.com

_Reviewers:_

- eieio@google.com (Zircon Scheduler)
- jamesr@google.com (Zircon)
- lindkvist@google.com (Starnix)
- claridge@google.com (Power)

_Consulted:_

- maniscalco@google.com

_Socialization:_

## Requirements

Supporting hierarchical job power management alongside interactive debugging on
processes and threads places six requirements on the kernel:

1. Suspending a job must suspend every thread in every descendant process and
   child job, and any thread, process, or child job created under a suspended
   job must inherit the suspension before executing any user-mode or
   restricted-mode instructions.
2. Callers must be able to wait on a single notification on the target job that
   is asserted if and only if the job is suspended and every thread in its
   subtree has reached a quiescent state. Tracking quiescence must not add
   synchronization overhead to normal thread execution when no job is suspended.
3. Suspending and resuming a job must permit the kernel to leave threads that
   remain blocked across the suspend window asleep without waking, scheduling,
   or retrying syscalls.
4. Running threads and threads mid-syscall (executing non-blocking kernel work
   or blocked in internal lock waits or kernel-mode page faults) must not count
   as quiescent until they stop running user-mode or restricted-mode code and
   any in-flight syscall has either returned or blocked in a user-facing wait.
5. Suspended threads in a job must present the same observable suspension
   contract as `zx_task_suspend` (`ZX_THREAD_SUSPENDED`,
   `ZX_THREAD_STATE_SUSPENDED`, and `zx_thread_read_state` /
   `zx_thread_write_state`), and `zx_job_suspend` must compose with
   `zx_task_suspend` on processes and threads without transiently reporting a
   suspended thread or job as unsuspended.
6. A thread must not be allowed to suspend any ancestor job containing its
   process, including the root job. Terminating a task while its containing job
   is suspended must proceed promptly without spuriously reporting
   already-quiescent threads as active.

## Design

### System call and constants

`zx_job_suspend` is declared in `<zircon/syscalls.h>` and `ZX_JOB_SUSPENDED` is
declared in `<zircon/types.h>` alongside the other `ZX_JOB_*` signals:

```c
#include <zircon/syscalls.h>
#include <zircon/types.h>

// Asserted by a job while it is suspended (see zx_job_suspend()) and
// every thread in its subtree is quiescent.
#define ZX_JOB_SUSPENDED __ZX_OBJECT_SIGNAL_7

zx_status_t zx_job_suspend(zx_handle_t handle, zx_handle_t* token);
```

`handle` must be of type `ZX_OBJ_TYPE_JOB` (`ZX_ERR_WRONG_TYPE` for any other
object type, including threads and processes; see [Scoping to `zx_job_suspend`
vs. polymorphic `zx_task_suspend_etc`](#scoping)) and have `ZX_RIGHT_WRITE` and
`ZX_RIGHT_ENUMERATE`. On success, `token` receives a handle to a
`ZX_OBJ_TYPE_SUSPEND_TOKEN` object with `ZX_DEFAULT_SUSPEND_TOKEN_RIGHTS`.

`zx_job_suspend` suspends all existing processes, threads, and child jobs in
`handle`'s subtree. Suspension is asynchronous: affected threads may still be
running when `zx_job_suspend` returns, and callers wait on `ZX_JOB_SUSPENDED`
(or `ZX_THREAD_SUSPENDED`) to observe quiescence. Any child job, process, or
thread created under a suspended job inherits the suspension before executing
any user-mode or restricted-mode instructions, even if sibling or parent tasks
are concurrently exiting. Multiple suspend tokens may be open on the same job
or on nested jobs at once, and each task in a subtree remains suspended until
every covering token closes; resuming when the last covering token closes is
likewise asynchronous, and the order in which tasks resume is unspecified. A
failed `zx_job_suspend` call (such as `ZX_ERR_BAD_STATE` or `ZX_ERR_NO_MEMORY`)
has no partial effect, and closing a suspend token cannot fail, even under
memory pressure.

### Thread suspension, blocking waits, and register state

Once suspended, a thread executes no user-mode or restricted-mode instructions
until every covering suspend token closes. Started non-exception threads clear
`ZX_THREAD_RUNNING`, assert `ZX_THREAD_SUSPENDED`, and report
`ZX_THREAD_STATE_SUSPENDED` in `zx_object_get_info(ZX_INFO_THREAD)`. Unstarted
threads remain `ZX_THREAD_STATE_NEW`, and threads blocked in an exception
remain `ZX_THREAD_STATE_BLOCKED_EXCEPTION` with `ZX_THREAD_RUNNING` asserted,
matching `zx_task_suspend`.

Blocking syscalls in progress keep their normal semantics across a
suspend/resume cycle: they complete with their normal results and never surface
a new error to userspace because of suspension. A thread suspended while blocked
in a wait may remain queued and consume a wakeup or packet while suspended (for
example, on a port shared with an unsuspended process outside the job). Whenever
a blocked wait completes while the thread is suspended (such as timer
expiration, a port, channel, futex, or pager wakeup, or `zx_task_kill`), the
thread still executes no user-mode or restricted-mode instructions until every
covering token closes, and `ZX_THREAD_SUSPENDED` and `ZX_JOB_SUSPENDED` remain
asserted.

`zx_thread_read_state` and `zx_thread_write_state` work on any thread reporting
`ZX_THREAD_STATE_SUSPENDED`. Calling either on a thread covered by a
`zx_job_suspend` token (even if it is also covered by `zx_task_suspend`) while
it reports `ZX_THREAD_STATE_SUSPENDED` may block until the target's register
state can be accessed. That wait has no deadline, but it ends once the target
thread runs and never depends on progress by any other userspace task. If all
covering suspend tokens close or the target terminates while waiting, the call
returns `ZX_ERR_BAD_STATE`, and killing the caller interrupts the wait. Both
calls observe and modify the thread's user-visible register state, and any state
written via `zx_thread_write_state` takes effect when the thread resumes
without an in-progress syscall overwriting the written registers; accessing
state may interrupt a blocked wait on the target, which then restarts
transparently on resume. The `zx_thread_read_state` and `zx_thread_write_state`
reference pages document this behavior.

This RFC does not change `zx_task_suspend`'s behavior. `zx_job_suspend` and
`zx_task_suspend` tokens compose in any attach and close order: a thread
remains suspended while any token from either syscall covers it, and attaching
or closing either token while another covering token remains open never
transiently clears `ZX_THREAD_SUSPENDED`, `ZX_THREAD_STATE_SUSPENDED`, or
`ZX_JOB_SUSPENDED`.

### `ZX_JOB_SUSPENDED` signal

A job asserts `ZX_JOB_SUSPENDED` if and only if at least one `zx_job_suspend`
token covers the job (opened on the job itself or an ancestor job, with its
suspension applied across the job's subtree) and every thread in every process
and child job in its subtree is quiescent:

* Created (`zx_thread_create`) but not yet started (`ZX_THREAD_STATE_NEW`),
* Suspended (`ZX_THREAD_STATE_SUSPENDED`),
* Blocked in an exception (`ZX_THREAD_STATE_BLOCKED_EXCEPTION`), or
* Terminating in kernel mode or dead (unable to execute further user-mode or
  restricted-mode instructions).

Once `ZX_JOB_SUSPENDED` is asserted, every thread in the subtree is stopped: it
executes no further user-mode or restricted-mode instructions until resume, and
any in-flight syscall has either returned (with its side effects visible) or is
blocked in a user-facing wait. Running threads and threads mid-syscall
(executing non-blocking kernel work or blocked in internal lock waits or
kernel-mode page faults) do not count as quiescent until they reach that point.
Because those in-flight operations delay quiescence, any pager or other
userspace service that kernel-mode work by threads in the suspended job depends
on -- such as a pager backing VMOs touched by syscalls or usercopy, or serving
`zx_vmo_op_range` `ZX_VMO_OP_COMMIT` on pager-backed VMOs -- must run outside
the suspended job. Otherwise the service can freeze before fulfilling the
request, preventing the job from becoming quiescent and `ZX_JOB_SUSPENDED` from
ever asserting.

An empty job asserts `ZX_JOB_SUSPENDED` once suspended. Closing the last
`zx_job_suspend` token on a job clears `ZX_JOB_SUSPENDED` on that job and on
every descendant job not covered by another token before `zx_handle_close`
returns (including during handle cleanup when the holding process dies), while
affected threads resume asynchronously. Closing a token followed immediately by
another `zx_job_suspend` call never spuriously asserts `ZX_JOB_SUSPENDED` from
stale state before the new suspension takes effect across the subtree.

Killing a task (`zx_task_kill` on a thread, process, or job) while a covering
`zx_job_suspend` token remains open never clears `ZX_JOB_SUSPENDED`: any thread
killed while already quiescent finishes terminating in kernel mode without
executing further user-mode or restricted-mode instructions, including when
closing an exception channel wakes a dying thread to exit. If a job terminates
(`ZX_JOB_TERMINATED`) while a covering token remains open, `ZX_JOB_SUSPENDED`
remains asserted until the last covering token closes.

### Errors

`zx_job_suspend` returns:

* `ZX_ERR_BAD_HANDLE`: `handle` is not a valid handle.
* `ZX_ERR_WRONG_TYPE`: `handle` is not a `ZX_OBJ_TYPE_JOB` handle.
* `ZX_ERR_ACCESS_DENIED`: `handle` lacks `ZX_RIGHT_WRITE` or
  `ZX_RIGHT_ENUMERATE`, or `handle` refers to a job whose subtree contains the
  calling process (which is always true of the root job).
* `ZX_ERR_INVALID_ARGS`: `token` is an invalid user pointer.
* `ZX_ERR_BAD_STATE`: The target job is dying or dead.
* `ZX_ERR_NO_MEMORY`: Kernel memory allocation failed.

## Implementation

The internal kernel and Starnix mechanics below describe the initial
implementation and may evolve without changing the syscall contract above.

### Initial Zircon implementation {#initial-zircon-implementation}

In the initial Zircon implementation, a blocked thread is suspendable in place
when it is sleeping interruptibly on a wait queue or in `zx_nanosleep` with
thread suspend signals unmasked and is not servicing a kernel-mode page fault
(kernel-mode faults mask suspend signals across the pager wait so internal locks
held during user-memory copies are never held while suspended). During a job
suspend walk, the kernel marks eligible sleepers suspended under their thread
lock -- flipping `ZX_THREAD_RUNNING` to `ZX_THREAD_SUSPENDED` -- without
unblocking them from their wait queues or sending cross-CPU interrupts. If all
covering tokens close while the sleeper is still waiting and its registers were
untouched, it resumes waiting in place without waking; if its wait completes
while suspended, it finishes the wait with its normal status and parks at the
kernel exit boundary. Running threads, runnable threads, and threads in
non-suspendable kernel paths have their pending suspend signal armed and remain
non-quiescent until they reach the kernel exit boundary.

`zx_thread_read_state` and `zx_thread_write_state` materialize architectural
state on demand: if the target thread is suspended in place inside a wait, the
kernel wakes just that thread with `ZX_ERR_INTERNAL_INTR_RETRY` and waits for it
to park at the kernel exit boundary before accessing its registers (so the vDSO
retries the interrupted blocking syscall on resume). Freeze and resume cycles
that never touch thread registers leave sleepers undisturbed. As a possible
future improvement, while a `zx_thread_read_state` or `zx_thread_write_state`
caller waits, the kernel could donate the caller's priority to the target thread
so a low-priority target unwinds promptly.

Each process and thread tracks job-suspend holds separately from direct
`zx_task_suspend` holds, and the initial implementation keeps `zx_task_suspend`
eager (waking in-place sleepers in its target with `ZX_ERR_INTERNAL_INTR_RETRY`
when attached). Suspending a single thread or a `ZX_PROCESS_SHARED` process in
place would otherwise let it consume single-waiter futex or port wakeups
(`zx_futex_wake_single_owner`, `zx_futex_wake(..., 1)`) meant for live peers,
and debuggers suspending a process read every thread's registers right away; any
future lazy `zx_task_suspend` implementation would need to handle that.

To avoid holding a single job lock while suspending or resuming thousands of
threads, a job snapshots references to its live child processes and child jobs
under the job lock and walks them outside the lock, while child creation checks
the parent job's active suspend state under that same lock to inherit active
holds. Top-level `zx_job_suspend` pre-allocates its snapshot before modifying
job state; if heap allocation fails during infallible token close or task
inheritance under memory pressure, the kernel falls back to an allocation-free
walk of live children under the job lock. The `O(threads)` resume walk runs
synchronously in the thread closing the last covering token (including during
handle-table cleanup when the holding process dies). Hierarchical quiescence
for `ZX_JOB_SUSPENDED` is tracked via per-process and per-job non-quiescent
counts gated behind a per-thread flag checked under the existing thread state
lock, so thread wakeups and sleeps when no job is suspended add no atomic
operations or process and job lock acquisitions.

### Starnix integration and rollout

In Starnix, Linux user code runs in [restricted mode][rfc-0261] while
`starnix_kernel` handles Linux syscalls and exceptions in normal mode on those
same threads. When `starnix_runner` calls `zx_job_suspend` on the container job,
threads running in restricted mode trap to kernel mode and stop before returning
to restricted or normal mode, while threads blocked in `starnix_kernel` normal
mode on `zx_futex_wait`, `zx_port_wait` (`epoll`, Binder, or `timerfd`), or
user-mode pager waits stay asleep across freeze and resume (or, if woken by a
hardware wake event while suspended, stay stopped before re-entering
`starnix_kernel` until `starnix_runner` acquires its wake lease and closes the
job token). Starnix satisfies the pager placement requirement above because its
pager runs in `starnix_runner`, outside the container job.

Starnix also uses `ZX_JOB_SUSPENDED`'s quiescence guarantee to synchronize Linux
wake locks without holding a lock across container freeze. `starnix_kernel`
drops its internal power-state lock before requesting suspension so tasks can
keep acquiring Linux wake locks (by signaling an eventpair shared with
`starnix_runner`) while the container freezes, and `starnix_runner` checks that
eventpair after `ZX_JOB_SUSPENDED` asserts, before releasing its wake lease.
Because `ZX_JOB_SUSPENDED` waits until every thread has stopped running
restricted or normal user code and every non-blocking syscall (including
`zx_object_signal_peer`) has returned, any wake lock acquired on the way down
signals the eventpair before `ZX_JOB_SUSPENDED` asserts, and no task can run
user code to change wake-lock state afterward until the token closes.

In `starnix_runner`, a `use_job_suspend` structured configuration flag selects
`zx_job_suspend`. A dedicated suspend worker thread running under a scheduler
role calls `zx_job_suspend(job, &token)`, waits for `ZX_JOB_SUSPENDED` (logging
any non-quiescent straggler threads if quiescence times out), and closes `token`
on resume, canceling the wait and closing the token if an in-flight suspend
future is dropped. Offloading those operations keeps resume walks off
low-capacity cores and leaves the runner's single-threaded async executor free
to serve pager and Inspect requests. At startup when `use_job_suspend` is
enabled, `starnix_runner` looks `zx_job_suspend` up dynamically via `dlsym` on
the vDSO (rather than linking to it directly, so the binary still loads on the
stable vDSO); if unavailable, it records the fallback in Inspect and uses the
existing per-process path. Runtime `zx_job_suspend` errors are reported as
suspend failures with no fallback.

Rollout proceeds in three phases ([RFC-0239][rfc-0239]):

1. Land `@next` `zx_job_suspend` in `<zircon/syscalls-next.h>` (available in
   the `@next` vDSO), `ZX_JOB_SUSPENDED` in `<zircon/types.h>` behind a
   `FUCHSIA_API_LEVEL_AT_LEAST(HEAD)` guard (the level at which `@next` vDSO
   declarations are available), the Zircon implementation, `use_job_suspend`
   (`default: false`) in `starnix_runner`, and `use_next_vdso: "true"` in
   `starnix_runner`'s component manifest (applied by the ELF runner with no
   separate security-policy allowlist entry).
2. Enable `use_job_suspend: true` on Starnix product configurations via software
   assembly and bake in CI and dogfood while monitoring suspend/resume trace
   spans, straggler diagnostics, and kernel diagnostic counters.
3. Promote `zx_job_suspend` from `@next` to a stable API level in
   `<zircon/syscalls.h>`, expose `ZX_JOB_SUSPENDED` unconditionally in
   `<zircon/types.h>`, enable `use_job_suspend` by default in
   `starnix_runner`, and remove the startup vDSO probe and legacy per-process
   loop once all supported API levels include `zx_job_suspend`.

## Performance

We measured five configurations across `n = 10` system suspend/resume cycles per
configuration on iris (8 arm64 cores: 1 prime, 5 mid, 2 little) running a
~160-process, ~3,000-thread Starnix container, with `kernel:sched` tracing
disabled to avoid `+1.3-4.7 ms` of trace overhead:

* `Per-process baseline`: Existing `starnix_runner` userspace worker pool
  calling `zx_task_suspend` on each process (~160 tokens) and waiting on each
  thread individually.
* `Eager job (caller)`: Prototype eager job-wide suspend benchmarked during
  hardware evaluation on the runner caller thread, waking all interruptible
  sleepers on freeze and resume.
* `Eager job (batched)`: Prototype eager job-wide suspend paired with an
  experimental kernel-side priority-ordered, batched scheduler unblock pass with
  the worker pinned to a single high-capacity core.
* `Lazy job (caller)`: `zx_job_suspend(job, &token)` on the runner caller thread
  with default scheduling.
* `Lazy job (worker)`: Proposed configuration -- `zx_job_suspend(job, &token)`
  and token close dispatched on `starnix_runner`'s dedicated suspend worker
  thread under a scheduler role.

Measured metrics (`mean +/- sd` across `n = 10` cycles):

* `Freeze`: Wall-clock time in `starnix_runner` to suspend the container and
  reach full quiescence (`suspend_processes` span).
* `Resume`: Wall-clock time in `starnix_runner` to release suspension across the
  container on wake (`resume_kernel` span).
* `Wake -> Relay`: Delay from the start of container resume until
  `starnix_kernel`'s event-relay thread wakes and forwards the pending wakeup
  event into the container.
* `Relay -> Lease`: Time from the wakeup event entering the container until the
  container's userspace power daemon processes the event and acquires its
  activity wake lease.
* `Skip Freeze` / `Skip Resume`: Percentage of container threads whose wakeup
  was avoided on freeze and on resume (measured via kernel diagnostic counters).

Container freeze/resume spans and wakeup avoidance (`mean +/- sd`, `n = 10`):

| Configuration | Freeze (ms) | Resume (ms) | Skip Freeze / Resume |
| :-- | :--: | :--: | :--: |
| Per-process baseline | 21.38 +/- 1.40 | 4.07 +/- 0.43 | n/a / n/a |
| Eager job (caller) | 22.64 +/- 5.05 | 9.23 +/- 2.66 | 0% / 0% |
| Eager job (batched) | 18.26 +/- 2.22 | 6.02 +/- 0.20 | 0% / 0% |
| Lazy job (caller) | 3.54 +/- 1.59 | 2.35 +/- 1.25 | 99.97% / 99.67% |
| Lazy job (worker) | 2.38 +/- 0.41 | 1.59 +/- 0.08 | 99.97% / 99.75% |

Post-resume container wake-path latencies (`mean +/- sd`, `n = 10`):

| Configuration | Wake -> Relay (ms) | Relay -> Lease (ms) |
| :-- | :--: | :--: |
| Per-process baseline | 0.27 +/- 0.10 | 6.62 +/- 0.72 |
| Eager job (caller) | 0.27 +/- 0.06 | 12.56 +/- 2.92 |
| Eager job (batched) | 2.33 +/- 0.04 | 7.43 +/- 2.11 |
| Lazy job (caller) | 0.24 +/- 0.04 | 4.62 +/- 1.26 |
| Lazy job (worker) | 0.27 +/- 0.04 | 4.15 +/- 0.63 |

`Lazy job (worker)` freezes the container 9x faster than the per-process
baseline (~2.4 ms vs. ~21.4 ms, eliminating ~7,000 syscalls per cycle) and ~33%
faster than `Lazy job (caller)` because running both `zx_job_suspend` and the
`ZX_JOB_SUSPENDED` wait on the suspend worker thread avoids contending with the
runner's single-threaded executor. On wake, instead of regressing `Resume` to
~9.2 ms and `Relay -> Lease` to ~12.6 ms like `Eager job (caller)`, `Lazy job
(worker)` cuts `Resume` by 2.6x (~1.6 ms vs. ~4.1 ms) and `Relay -> Lease` by
37% (~4.2 ms vs. ~6.6 ms) while keeping `Wake -> Relay` under 0.3 ms.

The proposed configuration is `Lazy job (worker)`, unpinned with a scheduler
role. Pinning the suspend worker thread to the prime core lowers `Resume`
further to `1.20 +/- 0.03 ms` (3.4x faster than baseline) and `Relay -> Lease`
to `3.66 +/- 0.44 ms`, but raises `Freeze` from `2.38 +/- 0.41 ms` to
`3.03 +/- 0.06 ms`; that CPU-pinning trade-off is a product tuning choice and
is not part of this proposal. Note also that `Eager job (batched)` changes both
batching and prime-core pinning relative to `Eager job (caller)`: on a second
unit of the same hardware, eager job suspend pinned to the prime core without
batching measured `Resume` at `5.30 +/- 0.28 ms`, confirming that pinning alone
does not remove the eager resume penalty.

Kernel diagnostic counters show why: `Lazy job (worker)` avoids waking over
99.9% of threads on freeze and over 99.7% on resume, unblocking only ~8 threads
per cycle that genuinely woke during suspend. By construction, when no job is
suspended, thread state transitions only check a per-thread flag under the
thread lock they already hold, adding no extra atomic operations or lock
acquisitions. End-to-end perfcompare on iris across 43 benchmark suites (~2,450
runtime metrics covering scheduler wakeup latency, Starnix input latency, app
launch, UI navigation, boot, idle CPU, and power) showed no statistically
significant runtime regressions. Ongoing regression monitoring tracks container
suspend and resume trace spans alongside those counters.

## Ergonomics

For container and lifecycle managers, `zx_job_suspend` replaces hundreds of
lines of process/thread enumeration, handle management, and retry loops with two
operations:

1. Call `zx_job_suspend(job, &token)` and wait on `ZX_JOB_SUSPENDED`.
2. Close `token` to resume the hierarchy.

`zx_job_suspend` preserves `zx_task_suspend`'s suspended-thread contract
(`ZX_THREAD_SUSPENDED`, `ZX_THREAD_STATE_SUSPENDED`, and `zx_thread_read_state`
/ `zx_thread_write_state`) while adding atomic whole-job quiescence notification
(`ZX_JOB_SUSPENDED`) and letting the kernel leave sleeping threads undisturbed
across freeze and resume.

## Backwards Compatibility

`zx_task_suspend` is unchanged: passing a job handle to `zx_task_suspend`
continues returning `ZX_ERR_WRONG_TYPE`, and thread and process suspension
retains its existing behavior, preserving CTS and core-test expectations. A
debugger that calls `zx_task_suspend` on a thread inside a job-suspended subtree
can see `ZX_THREAD_SUSPENDED` asserted right away, and a following
`zx_thread_read_state` may briefly block, whereas today these calls do not
block once `ZX_THREAD_SUSPENDED` is asserted; threads outside any job-suspended
subtree are unaffected.

`ZX_JOB_SUSPENDED` allocates `__ZX_OBJECT_SIGNAL_7` (`1u << 7`), which was
unused on job objects: bits `0..2` are generic object signals, bits `3..5` are
`ZX_JOB_TERMINATED` (`__ZX_OBJECT_SIGNALED`), `ZX_JOB_NO_JOBS`
(`__ZX_OBJECT_SIGNAL_4`), and `ZX_JOB_NO_PROCESSES` (`__ZX_OBJECT_SIGNAL_5`),
and `__ZX_OBJECT_SIGNAL_6` is used in-kernel for `ZX_JOB_NO_CHILDREN` (asserted
by every job when it has no child jobs or processes, omitted from public
headers, and currently consumed only by `RootJobObserver` on the root job).

## Security considerations

`zx_job_suspend` requires `ZX_RIGHT_WRITE | ZX_RIGHT_ENUMERATE` on the target
job handle (both rights are in `ZX_DEFAULT_JOB_RIGHTS`). This preserves the
authority boundary of the per-process workaround, which needed
`ZX_RIGHT_ENUMERATE` (plus `ZX_RIGHT_WRITE`) on the job to open and suspend
every child process. It adds no ambient authority or untrusted parsing
surfaces, and rejecting any job whose subtree contains the calling process
(including the root job) with `ZX_ERR_ACCESS_DENIED` prevents callers from
deadlocking themselves or ancestor system services.

Waiting for in-flight syscalls, internal kernel lock waits, and kernel-mode page
faults to finish before counting a thread as quiescent ensures `zx_job_suspend`
never freezes a thread while it holds internal kernel locks, and -- provided
pagers and other depended-upon services run outside the suspended job -- never
stalls a pager supplier before `ZX_JOB_SUSPENDED` asserts. Likewise, because
closing a suspend token is infallible even when heap allocation fails, memory
pressure can never leave a job permanently suspended.

## Privacy considerations

This proposal introduces kernel task-lifecycle synchronization primitives and
aggregate diagnostic counters; it does not collect, store, or transmit user or
personal data.

## Testing

Validation covers four layers:

* Kernel unit tests (including with lock-dependency checking enabled) covering
  nested and empty jobs, concurrent child creation, killed and dying subtrees,
  kill-while-quiescent stability, `ZX_ERR_BAD_STATE` rollback,
  allocation-failure paths, rapid re-suspend anti-flicker, kernel-internal
  waits, sleep-wakeup counters and on-demand register unwind in the initial
  implementation, and flicker-free `ZX_THREAD_SUSPENDED` and `ZX_JOB_SUSPENDED`
  across `zx_task_suspend` attach and detach.
* Zircon core tests exercising `zx_job_suspend` and `zx_task_suspend`
  handle-type and pointer checks, multi-process and nested-job trees,
  restricted-mode and normal-mode execution, blocking futex/port/timer/pager
  waits across suspend and resume, direct `zx_thread_read_state` and
  `zx_thread_write_state` under `zx_job_suspend` (without `zx_task_suspend`),
  wake-while-suspended transitions, `zx_task_suspend` attach/detach composition,
  and concurrent stress cycles.
* Starnix runner unit tests covering `zx_job_suspend`, async worker dispatch and
  cancellation, unavailable-vDSO fallback, Inspect telemetry, and
  quiescence-timeout straggler diagnostics.
* Multi-cycle system suspend-to-RAM and wakeup latency benchmarks on target
  hardware.

## Documentation

System call reference documentation for `zx_job_suspend` lives in
`//zircon/vdso/job.fidl` and generates its Zircon syscall reference page on
`fuchsia.dev`, alongside the `zx_task_suspend` cross-reference in
`//zircon/vdso/task.fidl` and updated `zx_thread_read_state` and
`zx_thread_write_state` pages generated from `//zircon/vdso/thread.fidl`.
The job object reference page at `//docs/reference/kernel_objects/job.md`
documents job signals, including `ZX_JOB_SUSPENDED`.

## Drawbacks, alternatives, and unknowns

### Scoping to `zx_job_suspend` vs. polymorphic `zx_task_suspend_etc` {#scoping}

We also considered exposing job suspension through `zx_task_suspend` or a
flag-bearing `zx_task_suspend_etc`:

* Adding `zx_task_suspend_etc(handle, options, &token)` with a
  `ZX_TASK_SUSPEND_LAZY` flag across threads, processes, and jobs. Outside of
  wait queues shared with unsuspended tasks, leaving blocked waiters asleep vs.
  waking and retrying them is an implementation choice rather than a separate
  mode callers want to select: debuggers attach to jobs via [job debugger
  exception channels][rfc-0281] rather than suspending whole job trees, while
  requesting in-place wait retention on individual threads or
  `ZX_PROCESS_SHARED` processes in a live job would hoard single-waiter wakeups
  from unsuspended peers. Scoping `zx_job_suspend(handle, &token)` to jobs with
  no `options` parameter keeps the ABI minimal and avoids silently broadening
  existing `zx_task_suspend` callers that accept arbitrary task handles; a
  flag-bearing `_etc` variant can still be added later if needed.
* Changing `zx_task_suspend` on threads and processes to leave blocked waiters
  asleep as well. `zx_job_suspend` and `zx_task_suspend` share the same
  suspended-thread contract, so this RFC leaves `zx_task_suspend`'s API
  unchanged while the initial implementation keeps thread and process suspension
  eager for the shared-queue wakeup and debugger reasons in [Initial Zircon
  implementation](#initial-zircon-implementation).

### Why `ZX_PROCESS_SUSPENDED` is omitted

Defining a symmetric `ZX_PROCESS_SUSPENDED` signal on processes was considered
and deferred because nothing currently consumes it and asserting it during job
suspend is not free. `starnix_kernel` registers a `ZX_PROCESS_TERMINATED` port
observer on every container process (~160 processes), so toggling a
process-level signal during job freeze and resume would add ~320 signal-observer
lock acquisitions and observer-list scans per cycle. Callers suspending a single
process with `zx_task_suspend` can wait on its threads today, and
`ZX_PROCESS_SUSPENDED` can be added later on an unused `__ZX_OBJECT_SIGNAL_*`
bit if a consumer emerges.

### Leaving lazily suspended threads findable in wait queues

To suspend sleeping threads in place without interrupting their syscalls, the
initial implementation leaves in-place suspended threads in their wait queues so
they stay findable by wake operations, `zx_task_kill`, eager `zx_task_suspend`,
on-demand `zx_thread_read_state` and `zx_thread_write_state`, and their own
deadline timers. We also considered making in-place suspended threads unfindable
by wake operations, either by unlinking them on suspend or by skipping them in
place during producer wakeups. Unlinking on suspend collapses back into eager
suspension: blocking syscalls keep per-wait state on the thread's kernel stack,
so resume cannot re-insert a thread without re-validating user conditions (such
as the user-memory futex word, pending signals, or port packet counts). That
forces unwinding with `ZX_ERR_INTERNAL_INTR_RETRY` and brings back `O(threads)`
wait-queue and priority-inheritance lock acquisitions along with the resume
retry storm.

Keeping in-place suspended threads findable avoids acquiring wait-queue or
priority-inheritance locks or modifying wait-queue trees on sleeping threads,
and preserves one-shot and thread-addressed wakeups without special cases.
Because `zx_job_suspend` freezes whole jobs rather than individual threads or
single shared processes, and a shared futex context (even across
`zx_process_create_shared`) never crosses a job boundary, `zx_job_suspend`
suspends every thread that can wait on or wake any futex in the job together.
The remaining consume-one edge case arises only when a thread inside a suspended
job shares a cross-job queue (such as a port handle transferred outside the job)
with an unsuspended external process: while queued, the suspended waiter can
dequeue a port packet in kernel mode and hold it at the kernel exit boundary
until the job resumes.

Skipping in-place suspended waiters during producer wakeups would avoid that
cross-job edge case, but introduces correctness hazards and fast-path costs:

* Stateless wakeups can be lost. Unlike ports or events, `zx_futex_wake` keeps
  no pending count once user memory is updated. If all waiters on a futex are
  suspended in place -- including mid-suspend-walk when an unvisited thread in
  the job calls `zx_futex_wake` on an already-suspended peer moments before
  suspending itself -- skipping them drops the wakeup permanently and deadlocks
  the waiter after resume (unless the kernel falls back to waking a suspended
  waiter anyway or evicts it with `ZX_ERR_INTERNAL_INTR_RETRY`).
* Semaphore count invariants break. Ports block on a kernel semaphore whose
  lock-free fast path requires a non-negative count only when its wait queue is
  empty, and requires every post on a non-empty queue to dequeue a waiter.
  Skipping still-queued waiters cannot record an unconsumed post without
  violating that invariant, forcing separate post accounting and wait-queue
  locking (plus waking threads to drain accumulated posts) on freeze and
  resume.
* Wait-queue priority order and priority inheritance degrade. Zircon's
  deadline-augmented wait-queue tree peeks the single best waiter in `O(1)` and
  cannot step past `k` skipped waiters in wake-priority order without popping
  and re-inserting them (`O(k log N)` rebalancing under interrupt-disabled
  locks). Stopping a skipped waiter from donating priority-inheritance pressure
  during a suspend walk would still require locking inheritance chains on freeze
  and resume.
* Thread-addressed and broadcast waits still need carve-outs. Reply waiters in
  `zx_channel_call` (where skipping the transaction-ID waiter would misroute its
  reply into the general channel queue), signal observers, user-pager events,
  `zx_task_kill`, `zx_task_suspend`, and on-demand `zx_thread_read_state` /
  `zx_thread_write_state` must remain findable regardless.

Leaving in-place suspended threads findable keeps Zircon's wait-queue and
semaphore fast paths untouched while avoiding intra-job hoarding by scoping lazy
suspension to jobs.

### Kernel-side priority-ordered and batched resume flags

During hardware prototyping, we implemented and benchmarked two kernel resume
options -- resuming threads in descending scheduler-weight order so
high-priority processes wake first, and unblocking woken threads in 32-thread
scheduler lock batches -- both under prototype eager job suspension (`Eager job
(batched)`) and combined with `zx_job_suspend`.

With the worker pinned to a single high-capacity core, eager suspension with
priority ordering and batching still trailed `zx_job_suspend` pinned to that
same core by 5x on `Resume` (~6.0 ms vs. ~1.2 ms) and 6x on `Freeze` (~18.3 ms
vs. ~3.0 ms) because it still paid the wait-queue eviction and vDSO retry storm.
Under `zx_job_suspend`, over 99.7% of threads skip wakeups on resume, leaving
only ~8 threads per cycle parked at the post-syscall suspend point. Adding a
two-phase hold-and-sort barrier forced the first child process in creation order
(`starnix_kernel`) to wait behind the full tree scan, increasing `Wake -> Relay`
by 10x (~0.3 ms to ~3.0 ms) and `Resume` by 2.4x (~1.2 ms to ~2.9 ms) on that
core while adding heap allocations and state complexity. Plain creation-order
tree traversal with `zx_job_suspend` is both faster and simpler.

### Userspace-only alternatives

We also benchmarked a hybrid userspace approach that acquired a job token on
freeze and ~160 per-process tokens to keep parallel userspace resume. On
hardware, walking both token sets slowed `Freeze` from ~21.4 ms to ~27.6 ms
(~29% slower) while still waking all ~3,000 sleeping threads during freeze.
Larger userspace worker pools around `zx_task_suspend` likewise cannot avoid
`O(threads)` syscalls, handle-table churn, or the wait-queue
`ZX_ERR_INTERNAL_INTR_RETRY` storm across CPUs.

## Prior art and references

Linux's cgroup v1 freezer originally woke sleeping tasks to herd them into
`__refrigerator()`, causing the same wakeup storms seen with eager suspension.
Linux 5.2 redesigned the cgroup v2 freezer (`cgroup.freeze`) around
`TASK_FREEZABLE` interruptible sleeps (`jobctl_trap_freeze`), leaving tasks
blocked in freezable kernel waits in place and trapping them at the usermode
return boundary only if woken while frozen. `zx_job_suspend` applies the same
principle to Zircon's capability-based job and wait-queue model.

* [`zx_task_suspend` syscall reference][task_suspend]
* [Issue 580132563: Job-level lazy task suspension for Starnix system
  suspend][fxbug-580132563]
* [RFC-0239: Platform Versioning in Practice][rfc-0239]
* [RFC-0261: Fast and Efficient User Space Kernel Emulation][rfc-0261]
* [RFC-0281: Architectural Exceptions and Job Debugger Exception
  Channels][rfc-0281]

[fxbug-580132563]: https://fxbug.dev/580132563
[rfc-0239]: /docs/contribute/governance/rfcs/0239_platform_versioning_in_practice.md
[rfc-0261]: /docs/contribute/governance/rfcs/0261_fast_and_efficient_user_space_kernel_emulation.md
[rfc-0281]: /docs/contribute/governance/rfcs/0281_architectural_exceptions_and_job_debugger_exception_channels.md
[task_suspend]: /reference/syscalls/task_suspend.md
